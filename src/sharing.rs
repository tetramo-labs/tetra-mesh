use crate::state::{Id, State, Store};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Http,
    Ws,
    Tcp,
    Files,
    Tetramote,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Service {
    pub kind: Kind,
    pub port: Option<u16>,
    pub guest: Option<String>,
    pub allowed: BTreeMap<Id, u64>,
}

pub type Catalog = BTreeMap<String, Kind>;

#[derive(Clone, Serialize, Deserialize)]
pub struct Upload {
    pub name: String,
    pub size: u64,
}

pub fn canonical(name: &str) -> String {
    match name.parse::<u16>() {
        Ok(port) => format!("port-{port}"),
        Err(_) => name.into(),
    }
}

pub fn valid(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

pub fn catalog(s: &State, peer: Id) -> Catalog {
    s.services
        .iter()
        .filter(|(_, svc)| svc.allowed.contains_key(&peer))
        .map(|(name, svc)| (name.clone(), svc.kind))
        .collect()
}

pub fn enable(
    s: &mut State,
    name: &str,
    port: Option<u16>,
    kind: Option<Kind>,
    guest: Option<String>,
    peers: &[String],
) -> Result<()> {
    ensure!(
        valid(name),
        "use a lowercase service name starting with a letter, up to 48 letters, digits or dashes"
    );
    let (expected, default_port) = match name {
        "ssh" => (Kind::Tcp, Some(22)),
        "ai" => (Kind::Http, Some(11434)),
        "gterm" => (Kind::Ws, Some(8737)),
        "paseo" => (Kind::Ws, Some(6767)),
        "files" => (Kind::Files, None),
        "tetramote" => (Kind::Tetramote, None),
        "t3" => bail!("use the T3 integration"),
        _ => (Kind::Http, None),
    };
    let kind = kind.unwrap_or(expected);
    ensure!(
        !matches!(
            name,
            "ssh" | "ai" | "files" | "tetramote" | "gterm" | "paseo"
        ) || kind == expected,
        "reserved service type"
    );
    let numbered = name
        .strip_prefix("port-")
        .and_then(|s| s.parse::<u16>().ok());
    ensure!(
        numbered.is_none() || port.is_none() || port == numbered,
        "port alias must match the target"
    );
    let port = port.or(default_port).or(numbered);
    match kind {
        Kind::Tetramote => {
            ensure!(
                name == "tetramote" && port.is_none(),
                "use enable tetramote without a port"
            );
            crate::bridge::guest_url(guest.as_deref().context("paste a Tetramote guest link")?)?;
        }
        Kind::Files => ensure!(
            name == "files" && port.is_none(),
            "use enable files without a port"
        ),
        _ => ensure!(
            port.is_some_and(|p| p > 0),
            "specify a nonzero loopback --port"
        ),
    }
    let mut svc = Service {
        kind,
        port,
        guest,
        allowed: BTreeMap::new(),
    };
    if let Some(old) = s.services.get(name) {
        ensure!(
            old.kind == kind && old.port == port && old.guest == svc.guest,
            "disable the old service before changing its target"
        );
        svc.allowed.clone_from(&old.allowed);
    }
    for p in peers {
        svc.allowed
            .entry(s.resolve(p)?)
            .or_insert_with(rand::random);
    }
    ensure!(
        s.services.len() < 1024 || s.services.contains_key(name),
        "service limit reached"
    );
    s.services.insert(name.into(), svc);
    Ok(())
}

pub fn grant(s: &mut State, name: &str, peer: &str, allow: bool) -> Result<()> {
    let id = s.resolve(peer)?;
    if name == "t3" {
        ensure!(s.t3_enabled, "enable t3 first");
        let allowed = s
            .t3_grants
            .get_or_insert_with(|| s.roster.members.keys().copied().collect());
        if allow {
            allowed.insert(id);
        } else {
            allowed.remove(&id);
        }
    } else {
        let allowed = &mut s
            .services
            .get_mut(name)
            .context("enable the service first")?
            .allowed;
        if allow {
            allowed.entry(id).or_insert_with(rand::random);
        } else {
            allowed.remove(&id);
        }
    }
    Ok(())
}

impl Upload {
    pub fn check(&self) -> Result<()> {
        ensure!(self.size <= 1024 * 1024 * 1024, "file exceeds 1 GiB");
        ensure!(
            !self.name.starts_with('.')
                && !self.name.contains(['/', '\\'])
                && !self.name.chars().any(char::is_control)
                && (1..=240).contains(&self.name.len()),
            "use a plain, visible filename of at most 240 bytes"
        );
        Ok(())
    }
    pub fn prepare(&self, store: &Store, id: Id) -> Result<tempfile::NamedTempFile> {
        self.check()?;
        let inbox = Store::open(store.0.join("inbox"))?;
        let dir = Store::open(inbox.0.join(id.to_string()))?;
        ensure!(!dir.0.join(&self.name).try_exists()?, "file already exists");
        Ok(tempfile::NamedTempFile::new_in(dir.0)?)
    }
    pub async fn receive(
        &self,
        temp: tempfile::NamedTempFile,
        mut reader: impl AsyncRead + Unpin,
    ) -> Result<()> {
        let (file, path) = temp.into_parts();
        let mut out = tokio::fs::File::from_std(file);
        let mut remaining = self.size;
        let mut buffer = vec![0; 65536];
        while remaining > 0 {
            let len = remaining.min(buffer.len() as u64) as usize;
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                reader.read(&mut buffer[..len]),
            )
            .await??;
            ensure!(n > 0, "truncated upload");
            out.write_all(&buffer[..n]).await?;
            remaining -= n as u64;
        }
        out.flush().await?;
        out.sync_all().await?;
        drop(out);
        let target = Path::new(&path).with_file_name(&self.name);
        path.persist_noclobber(target)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_uploads() {
        for name in [
            "",
            ".",
            "..",
            "/absolute",
            "dir/file",
            "a\\b",
            ".hidden",
            "bad\nname",
            "\0",
        ] {
            assert!(
                Upload {
                    name: name.into(),
                    size: 0
                }
                .check()
                .is_err()
            );
        }
        assert!(
            Upload {
                name: "a".into(),
                size: 1_073_741_825
            }
            .check()
            .is_err()
        );
    }

    #[tokio::test]
    async fn interrupted_upload_leaves_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = Upload {
            name: "example".into(),
            size: 5,
        };
        let output = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
        assert!(file.receive(output, &b"123"[..]).await.is_err());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn guest_handoff_rejects_other_origins_and_extra_fields() {
        let fields = format!("id={}&secret=guest-{}", "a".repeat(64), "b".repeat(32));
        for value in [
            format!("https://other.test/#{fields}"),
            format!("https://remote.tetramote.com/#{fields}&secret=invalid"),
            format!("https://remote.tetramote.com/#{fields}&account=other"),
        ] {
            assert!(crate::bridge::guest_url(&value).is_err());
        }
    }
}
